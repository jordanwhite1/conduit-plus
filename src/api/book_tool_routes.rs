//! Settings, status and rescan triggers for book tools (Shelfmark, LazyLibrarian) and the book
//! library servers they can ask to rescan.

use crate::auth::{AppState, RequireAdmin};
use crate::engines::book_servers::BookRescanResult;
use crate::engines::book_tools::BookToolStatus;
use axum::{extract::State, Json};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Deserialize, ToSchema)]
pub struct BookToolTestRequest {
    /// `shelfmark` or `lazylibrarian`.
    pub tool: String,
    pub url: String,
    /// Shelfmark or LazyLibrarian API key. Leave empty only when Shelfmark has no auth.
    #[serde(default)]
    pub api_key: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct BookToolTestResponse {
    pub success: bool,
    pub message: String,
    pub status: Option<BookToolStatus>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct BookRescanResponse {
    pub ok: bool,
    pub message: String,
    pub servers: Vec<BookRescanResult>,
}

#[utoipa::path(
    get,
    path = "/api/book-tools/status",
    tag = "Book servers",
    summary = "Status for Shelfmark and LazyLibrarian",
    responses((status = 200, body = Vec<BookToolStatus>))
)]
pub async fn get_status(_auth: RequireAdmin, State(state): State<AppState>) -> Json<Vec<BookToolStatus>> {
    let config = state.config.get().await;
    Json(crate::engines::book_tools::statuses(&config).await)
}

#[utoipa::path(
    post,
    path = "/api/book-tools/test",
    tag = "Book servers",
    summary = "Test a connection to Shelfmark or LazyLibrarian",
    request_body = BookToolTestRequest,
    responses((status = 200, body = BookToolTestResponse))
)]
pub async fn test_connection(_auth: RequireAdmin, State(state): State<AppState>, Json(req): Json<BookToolTestRequest>) -> Json<BookToolTestResponse> {
    let mut key = req.api_key.clone();
    if key == crate::config::SECRET_MASK {
        let config = state.config.get().await;
        let same_url = |saved: &str| saved.trim().trim_end_matches('/').eq_ignore_ascii_case(req.url.trim().trim_end_matches('/'));
        let saved = match req.tool.trim().to_ascii_lowercase().as_str() {
            "shelfmark" if same_url(&config.shelfmark.url) => Some(config.shelfmark.api_key.clone()),
            "lazylibrarian" | "lazy-librarian" | "lazy_librarian" if same_url(&config.lazylibrarian.url) => {
                Some(config.lazylibrarian.api_key.clone())
            }
            _ => None,
        };
        match saved {
            Some(t) if t.is_empty() => {
                return Json(BookToolTestResponse {
                    success: false,
                    message: "Enter the API key again to test this tool".into(),
                    status: None,
                });
            }
            Some(t) => key = t,
            None => {
                return Json(BookToolTestResponse {
                    success: false,
                    message: "Enter the API key again to test a changed address".into(),
                    status: None,
                });
            }
        }
    }
    match crate::engines::book_tools::test_connection(&req.tool, &req.url, &key).await {
        Ok(status) => {
            let label = match status.tool.as_str() {
                "shelfmark" => "Shelfmark",
                "lazylibrarian" => "LazyLibrarian",
                _ => "the book tool",
            };
            let version = status.version.as_deref().map(|v| format!(" {v}")).unwrap_or_default();
            Json(BookToolTestResponse {
                success: true,
                message: format!("Connected to {label}{version}."),
                status: Some(status),
            })
        }
        Err(e) => Json(BookToolTestResponse { success: false, message: e, status: None }),
    }
}

#[utoipa::path(
    post,
    path = "/api/book-tools/rescan",
    tag = "Book servers",
    summary = "Ask enabled Audiobookshelf and Kavita servers to scan their libraries",
    responses((status = 200, body = BookRescanResponse))
)]
pub async fn rescan(_auth: RequireAdmin, State(state): State<AppState>) -> Json<BookRescanResponse> {
    let config = state.config.get().await;
    let results = crate::engines::book_servers::rescan_enabled_servers(&config, &[], &state.db, "rescan requested in Settings").await;
    if results.is_empty() {
        return Json(BookRescanResponse {
            ok: false,
            message: "No Audiobookshelf or Kavita server is enabled with its address and token filled in.".into(),
            servers: Vec::new(),
        });
    }
    let ok = results.iter().all(|r| r.ok);
    let message = results.iter().map(|r| r.message.clone()).collect::<Vec<_>>().join(" · ");
    Json(BookRescanResponse { ok, message, servers: results })
}
