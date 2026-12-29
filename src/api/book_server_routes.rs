//! Settings and status for the book library servers (Audiobookshelf and Kavita).

use crate::auth::{AppState, RequireAdmin};
use crate::engines::book_servers::BookServerStatus;
use axum::{extract::State, Json};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

#[derive(Debug, Deserialize, ToSchema)]
pub struct BookServerTestRequest {
    /// `audiobookshelf` or `kavita`.
    pub server: String,
    pub url: String,
    /// The API token (Audiobookshelf) or Auth Key (Kavita).
    #[serde(default)]
    pub token: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct BookServerTestResponse {
    pub success: bool,
    pub message: String,
    pub status: Option<BookServerStatus>,
}

#[utoipa::path(
    get,
    path = "/api/book-servers/status",
    tag = "Book servers",
    summary = "Connection, libraries and counts for Audiobookshelf and Kavita",
    responses((status = 200, body = Vec<BookServerStatus>))
)]
pub async fn get_status(_auth: RequireAdmin, State(state): State<AppState>) -> Json<Vec<BookServerStatus>> {
    let config = state.config.get().await;
    Json(crate::engines::book_servers::statuses(&config).await)
}

#[utoipa::path(
    post,
    path = "/api/book-servers/test",
    tag = "Book servers",
    summary = "Test a connection to Audiobookshelf or Kavita",
    request_body = BookServerTestRequest,
    responses((status = 200, body = BookServerTestResponse))
)]
pub async fn test_connection(_auth: RequireAdmin, State(state): State<AppState>, Json(req): Json<BookServerTestRequest>) -> Json<BookServerTestResponse> {
    let mut token = req.token.clone();
    if token == crate::config::SECRET_MASK {
        let config = state.config.get().await;
        let saved = match req.server.as_str() {
            "audiobookshelf" if config.audiobookshelf.url.trim().trim_end_matches('/').eq_ignore_ascii_case(req.url.trim().trim_end_matches('/')) => Some(config.audiobookshelf.api_token.clone()),
            "kavita" if config.kavita.url.trim().trim_end_matches('/').eq_ignore_ascii_case(req.url.trim().trim_end_matches('/')) => Some(config.kavita.api_key.clone()),
            _ => None,
        };
        match saved {
            Some(t) if !t.is_empty() => token = t,
            _ => return Json(BookServerTestResponse { success: false, message: "Enter the token again to test a changed address".into(), status: None }),
        }
    }
    match crate::engines::book_servers::test_connection(&req.server, &req.url, &token).await {
        Ok(status) => {
            let message = if req.server == "kavita" && status.key_expiring {
                match status.key_expires_at.as_deref() {
                    Some(at) => format!("Connected. The Auth Key expires at {at} — make a new one before then."),
                    None => "Connected. The Auth Key has expired — make a new one.".to_string(),
                }
            } else {
                format!("Connected. {} libraries found.", status.libraries.len())
            };
            Json(BookServerTestResponse { success: true, message, status: Some(status) })
        }
        Err(e) => Json(BookServerTestResponse { success: false, message: e, status: None }),
    }
}
