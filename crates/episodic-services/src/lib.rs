//! Reusable application handlers shared by the REST API and the MCP Lambda.
//!
//! The REST Lambda crates re-export these route handlers. The MCP adapter uses
//! `dispatch` to execute the same route logic in-process after authenticating
//! its MCP-specific token and attaching the verified user identity.

pub mod catalog;
pub mod dashboard;
pub mod library;
pub mod progress;

use lambda_http::{Body, Response};
use shared::auth::AuthenticatedUser;
use std::error::Error;

pub async fn dispatch(
    method: &str,
    uri: &str,
    body: &str,
    user_id: &str,
) -> Result<Response<Body>, Box<dyn Error + Send + Sync>> {
    let mut request = lambda_http::http::Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::Text(body.to_owned()))?;
    request
        .extensions_mut()
        .insert(AuthenticatedUser(user_id.to_owned()));

    let path = request.uri().path();
    if path.starts_with("/api/v1/series/") || path == "/api/v1/series" {
        catalog::handle_request(request).await
    } else if path == "/api/v1/library" || path.starts_with("/api/v1/library/") {
        library::handle_request(request).await
    } else if path.starts_with("/api/v1/episodes/") {
        progress::handle_request(request).await
    } else if matches!(
        path,
        "/api/v1/releases" | "/api/v1/history" | "/api/v1/calendar"
    ) {
        dashboard::handle_request(request).await
    } else {
        let response = Response::builder()
            .status(404)
            .header("content-type", "application/json")
            .body(Body::Text(
                r#"{"error":{"code":"NOT_FOUND","message":"Route not found"}}"#.to_owned(),
            ))?;
        Ok(response)
    }
}
